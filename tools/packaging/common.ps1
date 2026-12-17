# Blushift 打包脚本公共函数（Windows PowerShell 5.1+ / pwsh 7+）。
#
# 由同目录下的 package-*.ps1 / verify-artifacts.ps1 / prepare-sidecar.ps1 / sign-tool-hook.ps1
# 点源（dot-source）引入：
#     . "$PSScriptRoot\common.ps1"
#
# 约定：
# - 所有路径都从脚本位置推导（不依赖当前工作目录），npm/pwsh 从任何目录调用都一致；
# - 尊重 CARGO_TARGET_DIR（构建与产物定位统一走 Get-CargoTargetDir）；
# - 只做只读探测 + 文件复制 + 外部构建命令调用，不改动 app 源码；
# - 产物统一输出到 <repo>\dist-packages\（已加入 .gitignore），并附 *.manifest.json；
# - 所有 .ps1 必须为 UTF-8 **带 BOM**（Windows PowerShell 5.1 才能正确解析中文）。
#Requires -Version 5.1
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# ---------------------------------------------------------------------------
# 路径
# ---------------------------------------------------------------------------
$script:PackagingDir = $PSScriptRoot
if (-not $script:PackagingDir) {
    $script:PackagingDir = Split-Path -Parent $MyInvocation.MyCommand.Path
}
$script:RepoRoot = (Resolve-Path (Join-Path $script:PackagingDir '..\..')).Path
$script:AppDir = Join-Path $script:RepoRoot 'app'
$script:TauriDir = Join-Path $script:AppDir 'src-tauri'
$script:TauriConfigPath = Join-Path $script:TauriDir 'tauri.conf.json'
$script:PackageJsonPath = Join-Path $script:AppDir 'package.json'
$script:CargoTomlPath = Join-Path $script:TauriDir 'Cargo.toml'
$script:DefaultOutDir = Join-Path $script:RepoRoot 'dist-packages'

# 离线包默认素材源（..\.. = 仓库根）
$script:DefaultMpvSource = Join-Path $script:RepoRoot '.scratch\mpv-full'
$script:DefaultJreSource = Join-Path $script:RepoRoot '.scratch\jre8\jdk8u514-b01-jre'

function Write-Section {
    param([Parameter(Mandatory = $true)][string]$Title)
    Write-Host ''
    Write-Host "==> $Title" -ForegroundColor Cyan
}

function Write-Note {
    param([Parameter(Mandatory = $true)][string]$Message)
    Write-Host "    $Message" -ForegroundColor DarkGray
}

function Write-Warn {
    param([Parameter(Mandatory = $true)][string]$Message)
    Write-Host "!!  $Message" -ForegroundColor Yellow
}

function Format-Bytes {
    param([Parameter(Mandatory = $true)][long]$Bytes)
    if ($Bytes -ge 1GB) {
        return ('{0:N2} GB' -f ($Bytes / 1GB))
    }
    if ($Bytes -ge 1MB) {
        return ('{0:N2} MB' -f ($Bytes / 1MB))
    }
    if ($Bytes -ge 1KB) {
        return ('{0:N1} KB' -f ($Bytes / 1KB))
    }
    return "$Bytes B"
}

function Get-FileSha256Hex {
    param([Parameter(Mandatory = $true)][string]$Path)
    return (Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash.ToLowerInvariant()
}

# ---------------------------------------------------------------------------
# 时间 / Git / 版本
# ---------------------------------------------------------------------------
function Format-BuildStamp {
    param([Parameter(Mandatory = $true)][datetime]$UtcDate)
    return $UtcDate.ToUniversalTime().ToString('yyyyMMdd-HHmmssZ')
}

function Get-BuildStamp {
    # UTC，文件名安全：20261128-030445Z
    return Format-BuildStamp -UtcDate (Get-Date).ToUniversalTime()
}

function Get-UtcTimestamp {
    return (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
}

function Get-GitInfo {
    $info = [ordered]@{
        available = $false
        head      = ''
        short     = ''
        dirty     = $false
        commit    = 'nogit'
    }
    try {
        $head = & git -C $script:RepoRoot rev-parse HEAD 2>$null
        if ($LASTEXITCODE -eq 0 -and $head) {
            $head = ([string]$head).Trim()
            $short = & git -C $script:RepoRoot rev-parse --short=12 HEAD 2>$null
            $short = ([string]$short).Trim()
            $statusOut = & git -C $script:RepoRoot status --porcelain 2>$null
            $dirty = $false
            if ($LASTEXITCODE -eq 0 -and $statusOut) {
                $dirty = ((@($statusOut) -join '').Trim().Length -gt 0)
            }
            $info.available = $true
            $info.head = $head
            $info.short = $short
            $info.dirty = $dirty
            $info.commit = if ($dirty) { "$short-dirty" } else { $short }
        }
    }
    catch {
        # 无 git 或命令失败：保持 nogit，不阻塞构建。
    }
    return [pscustomobject]$info
}

function Get-GitCommit {
    return (Get-GitInfo).commit
}

function Get-TauriConfigVersion {
    $config = Get-Content -LiteralPath $script:TauriConfigPath -Raw -Encoding UTF8 | ConvertFrom-Json
    if (-not $config.version) { throw "tauri.conf.json 缺少 version" }
    return [string]$config.version
}

function Get-TauriConfigProductName {
    $config = Get-Content -LiteralPath $script:TauriConfigPath -Raw -Encoding UTF8 | ConvertFrom-Json
    if (-not $config.productName) { throw "tauri.conf.json 缺少 productName" }
    return [string]$config.productName
}

function Get-PackageJsonVersion {
    $json = Get-Content -LiteralPath $script:PackageJsonPath -Raw -Encoding UTF8 | ConvertFrom-Json
    if (-not $json.version) { throw "app/package.json 缺少 version" }
    return [string]$json.version
}

function Get-CargoPackageVersion {
    $raw = Get-Content -LiteralPath $script:CargoTomlPath -Raw -Encoding UTF8
    $section = [regex]::Match($raw, '(?ms)^\s*\[package\](.*?)(?=^\s*\[|\Z)')
    if (-not $section.Success) { throw "Cargo.toml 缺少 [package] 段" }
    $m = [regex]::Match($section.Groups[1].Value, '(?m)^\s*version\s*=\s*"([^"]+)"')
    if (-not $m.Success) { throw "Cargo.toml [package] 缺少 version" }
    return $m.Groups[1].Value
}

# 审查报告 Nit 12：三处版本号（tauri.conf.json / package.json / Cargo.toml）必须一致。
# 返回 tauri.conf.json 版本（发布权威版本号）。
function Assert-VersionConsistency {
    $tauriVersion = Get-TauriConfigVersion
    $npmVersion = Get-PackageJsonVersion
    $cargoVersion = Get-CargoPackageVersion
    $mismatch = @()
    if ($npmVersion -ne $tauriVersion) { $mismatch += "app/package.json=$npmVersion" }
    if ($cargoVersion -ne $tauriVersion) { $mismatch += "app/src-tauri/Cargo.toml=$cargoVersion" }
    if ($mismatch.Count -gt 0) {
        throw ("版本号不一致：app/src-tauri/tauri.conf.json=$tauriVersion；" +
            ($mismatch -join '；') +
            "。发布前三处必须同步（见 docs/PACKAGING.md）。")
    }
    Write-Note "版本一致性：$tauriVersion（tauri.conf.json / package.json / Cargo.toml）"
    return $tauriVersion
}

function Get-ToolVersion {
    param([string]$Command, [string[]]$Arguments = @('--version'))
    try {
        $output = & $Command @Arguments 2>$null
        if ($LASTEXITCODE -ne 0 -or -not $output) { return $null }
        return (($output | Select-Object -First 1) -as [string]).Trim()
    }
    catch {
        return $null
    }
}

# 确保 Rust 工具链可被 tauri-cli 找到：默认安装位置不在 PATH 时临时补上。
function Ensure-CargoOnPath {
    if (Get-Command cargo -ErrorAction SilentlyContinue) { return }
    $cargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
    $cargoExe = Join-Path $cargoBin 'cargo.exe'
    if (Test-Path -LiteralPath $cargoExe) {
        $env:PATH = "$cargoBin;$env:PATH"
        Write-Warn "cargo 不在 PATH，已临时加入：$cargoBin"
    }
    else {
        throw "找不到 cargo（Rust 工具链）。请先安装 rustup / MSVC Build Tools 并确认 cargo 在 PATH。"
    }
}

# ---------------------------------------------------------------------------
# Cargo 目标目录 / Tauri 产物路径（尊重 CARGO_TARGET_DIR、--target triple）
# ---------------------------------------------------------------------------
function Get-CargoTargetDir {
    if ($env:CARGO_TARGET_DIR) {
        $dir = [string]$env:CARGO_TARGET_DIR
        if (-not [System.IO.Path]::IsPathRooted($dir)) {
            $dir = Join-Path $script:TauriDir $dir
        }
        return [System.IO.Path]::GetFullPath($dir)
    }
    return (Join-Path $script:TauriDir 'target')
}

function Get-CargoProfileDir {
    param([ValidateSet('release', 'debug')][string]$Profile = 'release')
    if ($Profile -eq 'release') { return 'release' }
    return 'debug'
}

function Resolve-CargoArtifactPath {
    param(
        [ValidateSet('release', 'debug')][string]$Profile = 'release',
        [string]$TargetTriple,
        [Parameter(Mandatory = $true)][string]$FileName
    )
    $root = Get-CargoTargetDir
    if ($TargetTriple) { $root = Join-Path $root $TargetTriple }
    return (Join-Path (Join-Path $root (Get-CargoProfileDir -Profile $Profile)) $FileName)
}

# 本次 release 构建相关路径（bundle、installer.nsi、主 exe、helper exe）。
function Get-TauriTargetPaths {
    param([string]$TargetTriple)
    $root = Get-CargoTargetDir
    if ($TargetTriple) { $root = Join-Path $root $TargetTriple }
    $releaseDir = Join-Path $root 'release'
    $bundleDir = Join-Path $releaseDir 'bundle'
    return [pscustomobject]@{
        TargetDir      = $root
        ReleaseDir     = $releaseDir
        BundleDir      = $bundleDir
        NsisBundleDir  = (Join-Path $bundleDir 'nsis')
        NsisScriptPath = (Join-Path (Join-Path $releaseDir 'nsis') 'x64\installer.nsi')
        AppExe         = (Join-Path $releaseDir 'blushift.exe')
        HelperExe      = (Join-Path $releaseDir 'blushift-drive-helper.exe')
    }
}

# 精确找到本次构建产出的 NSIS 安装包：<productName>_<version>_x64-setup.exe。
# 审查报告 Minor 10：不再回退“最新 *-setup.exe”，避免版本升级/并存时静默打错包。
function Get-NsisInstaller {
    param(
        [Parameter(Mandatory = $true)][string]$ExpectedVersion,
        [string]$TargetTriple
    )
    $paths = Get-TauriTargetPaths -TargetTriple $TargetTriple
    $product = Get-TauriConfigProductName
    $exact = Join-Path $paths.NsisBundleDir "${product}_${ExpectedVersion}_x64-setup.exe"
    if (-not (Test-Path -LiteralPath $exact -PathType Leaf)) {
        throw ("未找到本次构建的 NSIS 安装包：$exact" + [Environment]::NewLine +
            "请确认 tauri.conf.json 的 bundle.targets 含 `"nsis`" 且构建成功（或先运行 npm run package:thin / package:offline）。")
    }
    return (Get-Item -LiteralPath $exact)
}

# 审查报告 Minor 10：只匹配 blushift.exe，不再回退到“最新 *.exe”
# （多 bin 下可能误拾 blushift-drive-helper.exe）。
function Get-ReleaseAppExe {
    param([string]$TargetTriple)
    $paths = Get-TauriTargetPaths -TargetTriple $TargetTriple
    if (-not (Test-Path -LiteralPath $paths.AppExe -PathType Leaf)) {
        throw "未找到 release 主程序：$($paths.AppExe)（请先运行完整构建：npm run tauri build）"
    }
    return (Get-Item -LiteralPath $paths.AppExe)
}

# The desktop binary embeds the engine, WebUI and offline reference data.
# Check the uncompressed PE separately from the 1–30 MiB NSIS installer.
function Assert-ThinAppBinary {
    param([Parameter(Mandatory = $true)][string]$Path)
    $null = Assert-PeArchitecture -Path $Path -Expected 'x64' -Description 'Blushift'
    $size = (Get-Item -LiteralPath $Path).Length
    if ($size -lt 2MB -or $size -gt 48MB) {
        throw "thin 主程序体积异常：$(Format-Bytes $size)（预期 2–48 MiB）。"
    }
}

function Get-ReleaseHelperExe {
    param([string]$TargetTriple)
    $paths = Get-TauriTargetPaths -TargetTriple $TargetTriple
    if (-not (Test-Path -LiteralPath $paths.HelperExe -PathType Leaf)) {
        throw ("未找到 release UAC helper：$($paths.HelperExe)" + [Environment]::NewLine +
            "helper 由 beforeBuildCommand/beforeBundleCommand（npm run sidecar）构建；请运行 npm run sidecar 或完整构建。")
    }
    return (Get-Item -LiteralPath $paths.HelperExe)
}

# 运行 tauri build。ExtraArgs 直接追加到 `tauri build` 之后（如 --config、--verbose）。
# 本函数在失败时 throw；beforeBuildCommand 失败会让 tauri build 直接中止（非零退出）。
function Invoke-TauriBuild {
    param([string[]]$ExtraArgs = @())
    Ensure-CargoOnPath
    $npm = (Get-Command npm.cmd -ErrorAction SilentlyContinue)
    if (-not $npm) { $npm = (Get-Command npm -ErrorAction SilentlyContinue) }
    if (-not $npm) { throw "找不到 npm（构建前端静态资源需要）。" }
    Push-Location $script:AppDir
    try {
        # `npm run tauri -- build [args]` 等价于 `npm run tauri build`（后者在部分 npm 版本会吞掉尾随参数）。
        $argsList = @('run', 'tauri', '--', 'build') + $ExtraArgs
        Write-Note "命令：npm $($argsList -join ' ')（cwd=$script:AppDir）"
        & $npm.Source @argsList
        if ($LASTEXITCODE -ne 0) {
            throw "tauri build 失败（exit=$LASTEXITCODE）。完整日志见构建终端输出/CI 日志。"
        }
    }
    finally {
        Pop-Location
    }
}

# ---------------------------------------------------------------------------
# 断言 / 文件工具
# ---------------------------------------------------------------------------
function Assert-FileExists {
    param([Parameter(Mandatory = $true)][string]$Path, [string]$Description = '文件')
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "缺少$Description：$Path"
    }
}

function Assert-DirectoryExists {
    param([Parameter(Mandatory = $true)][string]$Path, [string]$Description = '目录')
    if (-not (Test-Path -LiteralPath $Path -PathType Container)) {
        throw "缺少$Description：$Path"
    }
}

function Get-NewestFile {
    param(
        [Parameter(Mandatory = $true)][string]$Directory,
        [Parameter(Mandatory = $true)][string]$Filter
    )
    $candidate = Get-ChildItem -LiteralPath $Directory -Filter $Filter -File -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTime -Descending |
        Select-Object -First 1
    if (-not $candidate) { return $null }
    return $candidate
}

function Copy-Artifact {
    param(
        [Parameter(Mandatory = $true)][System.IO.FileInfo]$Source,
        [Parameter(Mandatory = $true)][string]$DestinationName,
        [Parameter(Mandatory = $true)][string]$OutDir
    )
    $dest = Join-Path $OutDir $DestinationName
    Copy-Item -LiteralPath $Source.FullName -Destination $dest -Force
    $item = Get-Item -LiteralPath $dest
    return [ordered]@{
        file       = $item.Name
        sourcePath = $Source.FullName
        sizeBytes  = [long]$item.Length
        size       = Format-Bytes ([long]$item.Length)
        sha256     = Get-FileSha256Hex -Path $item.FullName
    }
}

function Write-JsonFile {
    param([Parameter(Mandatory = $true)]$Object, [Parameter(Mandatory = $true)][string]$Path)
    $parent = Split-Path -Parent $Path
    if ($parent -and -not (Test-Path -LiteralPath $parent)) {
        New-Item -ItemType Directory -Path $parent -Force | Out-Null
    }
    $json = $Object | ConvertTo-Json -Depth 12
    [System.IO.File]::WriteAllText($Path, $json + [Environment]::NewLine, (New-Object System.Text.UTF8Encoding($false)))
}

function Read-JsonFile {
    param([Parameter(Mandatory = $true)][string]$Path)
    Assert-FileExists -Path $Path -Description 'JSON 文件'
    return (Get-Content -LiteralPath $Path -Raw -Encoding UTF8 | ConvertFrom-Json)
}

# 安全读取 manifest 字段：审查报告 Minor 8（Set-StrictMode 下缺字段不得中断校验）。
function Get-ManifestProperty {
    param(
        $Object,
        [Parameter(Mandatory = $true)][string]$Name,
        $Default = $null
    )
    if ($null -eq $Object) { return $Default }
    if ($Object -is [System.Collections.IDictionary]) {
        if ($Object.Contains($Name)) { return $Object[$Name] }
        return $Default
    }
    $prop = $Object.PSObject.Properties[$Name]
    if ($null -eq $prop) { return $Default }
    return $prop.Value
}

# 枚举 payload 目录内全部文件并计算 SHA256（用于 OFFLINE-PAYLOAD.json 自描述清单）。
# ExcludeRelativePath 用于排除将要写入的自身清单文件，保证“清单声明值 == 清单外实际值”。
function Get-PayloadFileInventory {
    param(
        [Parameter(Mandatory = $true)][string]$Root,
        [string]$ExcludeRelativePath = ''
    )
    Assert-DirectoryExists -Path $Root -Description 'payload 目录'
    $files = New-Object System.Collections.Generic.List[object]
    $totalBytes = [long]0
    $items = @(Get-ChildItem -LiteralPath $Root -Recurse -File | Sort-Object FullName)
    foreach ($item in $items) {
        $rel = ($item.FullName.Substring($Root.Length + 1)) -replace '\\', '/'
        if ($ExcludeRelativePath -and ($rel -eq ($ExcludeRelativePath -replace '\\', '/'))) { continue }
        $entry = [ordered]@{
            path      = $rel
            sizeBytes = [long]$item.Length
            sha256    = Get-FileSha256Hex -Path $item.FullName
        }
        $files.Add($entry) | Out-Null
        $totalBytes += [long]$item.Length
    }
    return [pscustomobject]@{
        Files      = [object[]]$files
        TotalFiles = $files.Count
        TotalBytes = $totalBytes
    }
}

# ---------------------------------------------------------------------------
# manifest
# ---------------------------------------------------------------------------
function New-Manifest {
    param(
        [Parameter(Mandatory = $true)][string]$Variant,
        [Parameter(Mandatory = $true)][string]$Version,
        [Parameter(Mandatory = $true)][string]$Stamp,
        [Parameter(Mandatory = $true)][string]$BuildCommand,
        [Parameter(Mandatory = $true)][object[]]$Artifacts,
        [string]$StartedAtUtc,
        [hashtable]$Extra = @{}
    )
    $git = Get-GitInfo
    if (-not $StartedAtUtc) { $StartedAtUtc = Get-UtcTimestamp }
    # R101：schema=3 起 manifest 必含 sourceArchive（GPL 对应源码归档）与 gplCompliance 证据；
    # verify-artifacts 对 schema<3 的产物直接判失败（须用当前脚本重新打包）。
    $manifest = [ordered]@{
        schema       = 3
        product      = (Get-TauriConfigProductName)
        version      = $Version
        variant      = $Variant
        architecture = 'x64'
        startedAtUtc = $StartedAtUtc
        builtAtUtc   = Get-UtcTimestamp
        stamp        = $Stamp
        commit       = $git.commit
        source       = [ordered]@{
            gitHead     = $git.head
            shortCommit = $git.short
            treeClean   = (-not $git.dirty)
        }
        buildCommand = $BuildCommand
        toolchain    = [ordered]@{
            rustc = (Get-ToolVersion -Command 'rustc')
            cargo = (Get-ToolVersion -Command 'cargo')
            node  = (Get-ToolVersion -Command 'node')
            npm   = (Get-ToolVersion -Command 'npm.cmd' -Arguments @('--version'))
        }
        artifacts    = @($Artifacts)
        notes        = @()
    }
    foreach ($key in $Extra.Keys) {
        $manifest[$key] = $Extra[$key]
    }
    return $manifest
}

function Resolve-PackagingOutDir {
    param([string]$OutDir)
    if (-not $OutDir) { $OutDir = $script:DefaultOutDir }
    if (-not (Test-Path -LiteralPath $OutDir)) {
        New-Item -ItemType Directory -Path $OutDir -Force | Out-Null
    }
    return (Resolve-Path -LiteralPath $OutDir).Path
}

# ---------------------------------------------------------------------------
# deps-lock.json（仓库根单一真值源；R67）
# ---------------------------------------------------------------------------
# Rust（`deps/manifest.rs` 的 include_str!）与本目录打包脚本共用同一份 JSON：
# 组件版本 / 多源 URLs / size / SHA256 / 源码地址 / 固定子文件哈希都只改一处。
$script:DepsLockPath = Join-Path $script:RepoRoot 'deps-lock.json'

function Read-DepsLock {
    [CmdletBinding()]
    param([string]$Path)
    if (-not $Path) { $Path = $script:DepsLockPath }
    Assert-FileExists -Path $Path -Description 'deps-lock.json（仓库根单一真值源）'
    try {
        $document = Get-Content -LiteralPath $Path -Raw -Encoding UTF8 | ConvertFrom-Json
    }
    catch {
        throw "deps-lock.json JSON 解析失败（$Path）：$($_.Exception.Message)"
    }
    if ([int]$document.schema -ne 1) {
        throw "deps-lock.json schema=$($document.schema) 不受支持（期望 1）"
    }
    if ($null -eq $document.components) { throw 'deps-lock.json 缺 components' }
    return [ordered]@{
        Document = $document
        Sha256   = (Get-FileSha256Hex -Path $Path)
        Path     = (Resolve-Path -LiteralPath $Path).Path
    }
}

function Get-DepsLockComponent {
    param(
        [Parameter(Mandatory = $true)]$Lock,
        [Parameter(Mandatory = $true)][string]$Key
    )
    $property = $Lock.Document.components.PSObject.Properties[$Key]
    if ($null -eq $property) { throw "deps-lock.json 缺组件 $Key" }
    return $property.Value
}

function Get-DepsLockPinnedHash {
    param(
        [Parameter(Mandatory = $true)]$Lock,
        [Parameter(Mandatory = $true)][string]$ComponentKey,
        [Parameter(Mandatory = $true)][string]$FileName
    )
    $component = Get-DepsLockComponent -Lock $Lock -Key $ComponentKey
    $pinned = $component.pinnedBinaries
    if ($null -eq $pinned) { return $null }
    $property = $pinned.PSObject.Properties[$FileName]
    if ($null -eq $property) { return $null }
    return ([string]$property.Value).ToLowerInvariant()
}

function Get-DepsLockSourceArchiveUrl {
    param(
        [Parameter(Mandatory = $true)]$Lock,
        [Parameter(Mandatory = $true)][string]$ComponentKey
    )
    $component = Get-DepsLockComponent -Lock $Lock -Key $ComponentKey
    return [string]$component.sourceArchiveUrl
}

# ---------------------------------------------------------------------------
# 7-Zip（只读校验安装包内容；不运行安装器）
# ---------------------------------------------------------------------------
# 只有完整版 7z.exe 带 NSIS 解析器；standalone 7za/7zr 不支持 NSIS。
function Find-SevenZip {
    $names = @('7z.exe', '7za.exe', '7zr.exe')
    foreach ($name in $names) {
        $cmd = Get-Command $name -ErrorAction SilentlyContinue
        if ($cmd) { return $cmd.Source }
    }
    return (Find-SevenZipFull)
}

function Find-SevenZipFull {
    $candidates = @()
    $cmd = Get-Command 7z.exe -ErrorAction SilentlyContinue
    if ($cmd) { $candidates += $cmd.Source }
    $candidates += @(
        'C:\Program Files\7-Zip\7z.exe',
        'C:\Program Files (x86)\7-Zip\7z.exe',
        (Join-Path $env:LOCALAPPDATA '7-Zip\7z.exe'),
        (Join-Path $env:USERPROFILE 'scoop\apps\7zip\current\7z.exe'),
        (Join-Path $env:ProgramData 'chocolatey\bin\7z.exe')
    )
    foreach ($candidate in $candidates) {
        if ($candidate -and (Test-Path -LiteralPath $candidate -PathType Leaf)) {
            return (Resolve-Path -LiteralPath $candidate).Path
        }
    }
    return $null
}

function Assert-SevenZipFull {
    param([Parameter(Mandatory = $true)][string]$Path)
    Assert-FileExists -Path $Path -Description '7-Zip 可执行文件'
    $leaf = Split-Path -Leaf $Path
    if ($leaf -ine '7z.exe') {
        throw ("提供的 7-Zip 不是完整版 7z.exe（实际：$leaf）：$Path" + [Environment]::NewLine +
            "7za/7zr standalone 不含 NSIS 解析器，无法只读解包 NSIS 安装器；请安装完整版 7-Zip（含 7z.exe）。")
    }
}

# 把 NSIS 安装包解包到临时目录（只读校验；调用方负责 Remove-ExpandTemp 清理）。
function Expand-InstallerToTemp {
    param(
        [Parameter(Mandatory = $true)][string]$InstallerPath,
        [Parameter(Mandatory = $true)][string]$SevenZipPath,
        [string]$TempParent
    )
    Assert-FileExists -Path $InstallerPath -Description '安装包'
    if (-not $TempParent) { $TempParent = [System.IO.Path]::GetTempPath() }
    $tmp = Join-Path $TempParent ("blushift-inspect-" + [guid]::NewGuid().ToString('N'))
    try {
        New-Item -ItemType Directory -Path $tmp -Force | Out-Null
        & $SevenZipPath x $InstallerPath ("-o" + $tmp) -y -bd | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "7z 解包安装器失败（exit=$LASTEXITCODE）：$InstallerPath" }
        $files = @(Get-ChildItem -LiteralPath $tmp -Recurse -File |
            ForEach-Object { $_.FullName.Substring($tmp.Length + 1) })
        return [pscustomobject]@{ Root = $tmp; Files = $files }
    }
    catch {
        if (Test-Path -LiteralPath $tmp) {
            Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
        }
        throw
    }
}

function Remove-ExpandTemp {
    param($Expanded)
    if ($null -eq $Expanded) { return }
    $root = Get-ManifestProperty -Object $Expanded -Name 'Root'
    if ($root -and (Test-Path -LiteralPath $root)) {
        Remove-Item -LiteralPath $root -Recurse -Force -ErrorAction SilentlyContinue
    }
}

# 列出 NSIS 安装包内部文件（7z 支持 NSIS 格式），全程只解包到临时目录再删除，
# 不执行安装器、不写注册表/开始菜单。
function Get-InstallerFileList {
    param(
        [Parameter(Mandatory = $true)][string]$InstallerPath,
        [Parameter(Mandatory = $true)][string]$SevenZipPath
    )
    $expanded = Expand-InstallerToTemp -InstallerPath $InstallerPath -SevenZipPath $SevenZipPath
    try {
        return , ([object[]]$expanded.Files)
    }
    finally {
        Remove-ExpandTemp -Expanded $expanded
    }
}

# 解析 Tauri 生成的 installer.nsi 中的资源/二进制 File 指令（"/oname=<目标>" "<源>"）。
function Get-NsisFileTargets {
    param([Parameter(Mandatory = $true)][string]$NsisScriptPath)
    Assert-FileExists -Path $NsisScriptPath -Description 'NSIS 脚本（installer.nsi）'
    $targets = New-Object System.Collections.Generic.List[object]
    $lines = Get-Content -LiteralPath $NsisScriptPath -Encoding UTF8
    $regex = '^\s*File\s+/a\s+"/oname=([^"]+)"\s+"([^"]*)"'
    foreach ($line in $lines) {
        $m = [regex]::Match($line, $regex, [System.Text.RegularExpressions.RegexOptions]::IgnoreCase)
        if ($m.Success) {
            $targets.Add([pscustomobject]@{
                    Target = $m.Groups[1].Value
                    Source = $m.Groups[2].Value
                }) | Out-Null
        }
    }
    return , ([object[]]$targets)
}

function ConvertTo-NormalizedTargetPath {
    param([Parameter(Mandatory = $true)][string]$Target)
    return (($Target -replace '\\', '/').TrimStart('/'))
}

# 把 installer.nsi 复制为 dist-packages 内的校验证据文件（审查报告 Major 3：
# 校验对象必须与安装包本身绑定，不能共用一个会被后续构建覆盖的 target 路径）。
function Copy-InstallerEvidence {
    param(
        [Parameter(Mandatory = $true)][string]$NsisScriptPath,
        [Parameter(Mandatory = $true)][string]$OutDir,
        [Parameter(Mandatory = $true)][string]$BaseName
    )
    Assert-FileExists -Path $NsisScriptPath -Description 'NSIS 脚本（installer.nsi）'
    $source = Get-Item -LiteralPath $NsisScriptPath
    return (Copy-Artifact -Source $source -DestinationName "$BaseName.installer.nsi" -OutDir $OutDir)
}

# ---------------------------------------------------------------------------
# PE 头校验（只读；审查报告 Major 4：仅允许 Windows x64）
# ---------------------------------------------------------------------------
function Get-PeInfo {
    param([Parameter(Mandatory = $true)][string]$Path)
    Assert-FileExists -Path $Path -Description 'PE 文件'
    $fs = [System.IO.File]::Open($Path, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, [System.IO.FileShare]::ReadWrite)
    try {
        $br = New-Object System.IO.BinaryReader($fs)
        if ($fs.Length -lt 0x40) { throw "PE 文件过短：$Path" }
        $fs.Position = 0x3C
        $peOffset = $br.ReadInt32()
        if ($peOffset -lt 0 -or ($peOffset + 24) -gt $fs.Length) { throw "PE 头偏移非法：$Path" }
        $fs.Position = $peOffset
        $signature = $br.ReadUInt32()
        if ($signature -ne 0x00004550) { throw "不是有效 PE 文件（缺 PE\0\0 签名）：$Path" }
        $machine = $br.ReadUInt16()
        $architecture = switch ([int]$machine) {
            0x8664 { 'x64' }
            0x014c { 'x86' }
            0xAA64 { 'arm64' }
            default { ('0x{0:X4}' -f [int]$machine) }
        }
        $subsystem = 0
        $subsystemOffset = $peOffset + 24 + 68
        if ($subsystemOffset + 2 -le $fs.Length) {
            $fs.Position = $subsystemOffset
            $subsystem = $br.ReadUInt16()
        }
        return [pscustomobject]@{
            Path         = $Path
            Machine      = [int]$machine
            Architecture = $architecture
            Subsystem    = [int]$subsystem
        }
    }
    finally {
        $fs.Dispose()
    }
}

function Assert-PeArchitecture {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [string]$Expected = 'x64',
        [string]$Description = 'PE 文件'
    )
    $info = Get-PeInfo -Path $Path
    if ($info.Architecture -ne $Expected) {
        $machineText = 'Machine=0x{0:X4}' -f $info.Machine
        throw ("$Description 不是 Windows $Expected 二进制（实际：$($info.Architecture)，" +
            $machineText + "）：$Path")
    }
    return $info
}

# ---------------------------------------------------------------------------
# Authenticode 签名（审查报告 Major 5：signed 必须实测而非硬编码）
# ---------------------------------------------------------------------------
function Get-CodeSignatureInfo {
    param([Parameter(Mandatory = $true)][string]$Path)
    Assert-FileExists -Path $Path -Description '待校验签名的文件'
    $result = [ordered]@{
        path          = $Path
        status        = 'Unavailable'
        statusMessage = ''
        signerSubject = $null
        thumbprint    = $null
    }
    $cmd = Get-Command Get-AuthenticodeSignature -ErrorAction SilentlyContinue
    if (-not $cmd) {
        $result.statusMessage = '当前环境不提供 Get-AuthenticodeSignature'
        return [pscustomobject]$result
    }
    try {
        $sig = Get-AuthenticodeSignature -FilePath $Path -ErrorAction Stop
        $result.status = [string]$sig.Status
        $result.statusMessage = [string]$sig.StatusMessage
        if ($sig.SignerCertificate) {
            $result.signerSubject = [string]$sig.SignerCertificate.Subject
            $result.thumbprint = [string]$sig.SignerCertificate.Thumbprint
        }
    }
    catch {
        $result.status = 'Error'
        $result.statusMessage = $_.Exception.Message
    }
    return [pscustomobject]$result
}

# ---------------------------------------------------------------------------
# 安装包内容校验（thin/offline 共用；package-*.ps1 与 verify-artifacts.ps1 共用）
# ---------------------------------------------------------------------------
# 设计要点（审查报告 Blocking 1 / Major 3）：
# - 任何“明确检出缺失/禁出项”都 throw（调用方 catch 后返回非零退出码，不再静默产出）；
# - 7-Zip 完整版解包成功但缺少 payload 时直接 throw，**不降级**到 installer.nsi；
# - 无完整版 7z.exe 时显式标记 method=installer-nsi、verified=false，仅做指令级结构校验；
#   发布/CI 可传 -RequireFullVerification（-Strict）要求必须 7z 解包验证。
#
# PayloadFiles: OFFLINE-PAYLOAD.json 中的 files 数组（[{path,sizeBytes,sha256}]，路径相对 data/deps）。
# RequiredPayloadPaths: 必须存在的 payload 相对路径（相对 PayloadPrefix）。
function Test-InstallerPayloadContent {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory = $true)][string]$InstallerPath,
        [Parameter(Mandatory = $true)][string]$NsisScriptPath,
        [object[]]$PayloadFiles = @(),
        [string]$PayloadPrefix = 'data/deps',
        [string[]]$RequiredTopLevelFiles = @('blushift-drive-helper.exe'),
        [string[]]$RequiredPayloadPaths = @(),
        [string[]]$ExtraExpectedTargets = @(),
        [string[]]$ForbiddenFragments = @('libmmbd64.dll', 'libmmbd.dll', 'mpv-register', 'mpv-unregister', 'makemkvcon', 'makemkv', 'keydb.cfg', 'keydb'),
        [string]$SevenZipPath,
        [ValidateSet('none', 'key', 'all')][string]$HashMode = 'key',
        [switch]$RequireFullVerification
    )
    Assert-FileExists -Path $InstallerPath -Description '安装包'
    $prefix = ($PayloadPrefix -replace '\\', '/').TrimEnd('/')
    $targets = Get-NsisFileTargets -NsisScriptPath $NsisScriptPath
    $normalized = @($targets | ForEach-Object { ConvertTo-NormalizedTargetPath -Target $_.Target })
    $nsisSha256 = Get-FileSha256Hex -Path $NsisScriptPath
    $nsiTime = (Get-Item -LiteralPath $NsisScriptPath).LastWriteTimeUtc

    Write-Note "NSIS 证据脚本：$NsisScriptPath（File 指令 $($targets.Count) 条）"

    # --- 1) 禁出项（EULA / 不重分发组件）---
    $forbiddenHits = @()
    foreach ($fragment in $ForbiddenFragments) {
        $hit = @($normalized | Where-Object { $_.IndexOf($fragment, [System.StringComparison]::OrdinalIgnoreCase) -ge 0 })
        if ($hit.Count -gt 0) { $forbiddenHits += "$fragment（$($hit[0])）" }
    }
    if ($forbiddenHits.Count -gt 0) {
        throw "安装包包含禁止分发的组件：$($forbiddenHits -join '；')（见 docs/DEPENDENCIES.md 分发策略）"
    }

    # --- 2) 顶层必需文件（UAC helper 等）---
    $topLevelCounts = @{}
    foreach ($name in $RequiredTopLevelFiles) {
        $count = @($normalized | Where-Object { $_ -eq $name }).Count
        $topLevelCounts[$name] = $count
        if ($count -eq 0) {
            throw "安装包缺少顶层文件：$name（当前安装包 File 指令：$($normalized -join ', ')）"
        }
        if ($count -gt 1) {
            throw "安装包内顶层文件重复 $count 次：$name（打包链路存在重复覆盖，见 docs/PACKAGING.md）"
        }
    }

    # --- 3) payload 清单（结构级：每个声明文件都必须有对应 File 指令）---
    $payloadTargets = @($normalized | Where-Object { $_ -like "$prefix/*" })
    $declaredExpected = @()
    foreach ($file in $PayloadFiles) {
        $rel = [string](Get-ManifestProperty -Object $file -Name 'path')
        if (-not $rel) { throw 'payload 清单存在缺少 path 的文件条目' }
        $declaredExpected += "$prefix/$((($rel -replace '\\', '/').TrimStart('/')))"
    }
    foreach ($extra in $ExtraExpectedTargets) {
        $declaredExpected += (ConvertTo-NormalizedTargetPath -Target $extra)
    }
    $missing = @()
    foreach ($expected in $declaredExpected) {
        if (-not (@($normalized | Where-Object { $_ -eq $expected }).Count -gt 0)) {
            $missing += $expected
        }
    }
    if ($missing.Count -gt 0) {
        $show = @($missing | Select-Object -First 10) -join ', '
        $more = if ($missing.Count -gt 10) { " 等 $($missing.Count) 项" } else { '' }
        throw "安装包缺少 payload 文件（$($missing.Count) 项）：$show$more"
    }
    if ($PayloadFiles.Count -gt 0) {
        $expectedCount = $PayloadFiles.Count + @($ExtraExpectedTargets).Count
        if ($payloadTargets.Count -ne $expectedCount) {
            throw ("安装包 payload File 指令数不符：声明 $expectedCount 条，实际 $($payloadTargets.Count) 条。" +
                "可能混入了其它构建的 installer.nsi 或 payload 被裁剪。")
        }
    }
    foreach ($required in $RequiredPayloadPaths) {
        $norm = "$prefix/$((($required -replace '\\', '/').TrimStart('/')))"
        if (-not (@($normalized | Where-Object { $_ -eq $norm }).Count -gt 0)) {
            throw "安装包缺少必需 payload：$norm"
        }
    }

    # --- 4) 7-Zip 完整版解包校验（权威）---
    $result = [ordered]@{
        verified             = $false
        method               = 'installer-nsi'
        detail               = ''
        nsisFile             = (Split-Path -Leaf $NsisScriptPath)
        nsisSha256           = $nsisSha256
        nsisLastWriteUtc     = $nsiTime.ToString('yyyy-MM-ddTHH:mm:ssZ')
        nsisFileInstruction  = $targets.Count
        helperFileCount      = [string]$topLevelCounts['blushift-drive-helper.exe']
        topLevelFileCounts   = $topLevelCounts
        payloadFileCount     = $payloadTargets.Count
        payloadDeclaredCount = $PayloadFiles.Count
        forbiddenChecked     = @($ForbiddenFragments)
        hashMode             = 'none'
    }

    $sevenZip = $SevenZipPath
    if (-not $sevenZip) { $sevenZip = Find-SevenZipFull }
    if ($sevenZip) {
        Assert-SevenZipFull -Path $sevenZip
        Write-Note "7-Zip 完整版解包校验：$sevenZip"
        $expanded = $null
        try {
            $expanded = Expand-InstallerToTemp -InstallerPath $InstallerPath -SevenZipPath $sevenZip
            $extracted = @($expanded.Files | ForEach-Object { ConvertTo-NormalizedTargetPath -Target $_ })
            # 7z 解出的相对路径可能带前缀（$INSTDIR 等）；用后缀匹配，避免依赖解包布局。
            $missingExtracted = @()
            foreach ($expected in $declaredExpected) {
                $hit = @($extracted | Where-Object { ($_ -eq $expected) -or $_.EndsWith("/$expected") }).Count
                if ($hit -eq 0) { $missingExtracted += $expected }
            }
            foreach ($top in $RequiredTopLevelFiles) {
                $hit = @($extracted | Where-Object { ($_ -eq $top) -or $_.EndsWith("/$top") }).Count
                if ($hit -eq 0) { $missingExtracted += $top }
            }
            if ($missingExtracted.Count -gt 0) {
                throw "7-Zip 解包后安装包缺少文件（$($missingExtracted.Count) 项）：$((@($missingExtracted | Select-Object -First 10)) -join ', ')"
            }
            # 可选：校验解出的 payload 文件哈希（key：mpv.exe / java.exe / jvm.dll；all：全部）
            $hashChecked = 0
            if ($HashMode -ne 'none' -and $PayloadFiles.Count -gt 0) {
                $candidateFiles = $PayloadFiles
                if ($HashMode -eq 'key') {
                    $keyNames = @('mpv.exe', 'bin/java.exe', 'bin/server/jvm.dll')
                    $candidateFiles = @($PayloadFiles | Where-Object {
                            $p = [string](Get-ManifestProperty -Object $_ -Name 'path')
                            $p -and ($keyNames -contains (($p -replace '\\', '/').TrimStart('/')))
                        })
                }
                foreach ($file in $candidateFiles) {
                    $rel = (([string](Get-ManifestProperty -Object $file -Name 'path')) -replace '\\', '/').TrimStart('/')
                    $expectedTarget = "$prefix/$rel"
                    $match = @($expanded.Files | Where-Object {
                            $n = ConvertTo-NormalizedTargetPath -Target $_
                            ($n -eq $expectedTarget) -or $n.EndsWith("/$expectedTarget")
                        } | Select-Object -First 1)
                    if ($match.Count -eq 0) { continue }
                    $full = Join-Path $expanded.Root $match[0]
                    $actual = Get-FileSha256Hex -Path $full
                    $expectedHash = [string](Get-ManifestProperty -Object $file -Name 'sha256')
                    if ($expectedHash -and ($actual -ne $expectedHash.ToLowerInvariant())) {
                        throw "payload 哈希不符：$rel（声明=$expectedHash 实际=$actual）"
                    }
                    $hashChecked++
                }
            }
            $result.verified = $true
            $result.method = '7z-extract'
            $result.hashMode = $HashMode
            $result.detail = "通过（7-Zip 完整版解包）：payload $($PayloadFiles.Count) 个文件 + 顶层 $($RequiredTopLevelFiles -join '/')；哈希校验 $hashChecked 个"
            Write-Note $result.detail
        }
        finally {
            Remove-ExpandTemp -Expanded $expanded
        }
    }
    else {
        $result.detail = '降级：未找到完整版 7z.exe，仅做 installer.nsi File 指令级校验（payload 声明/计数/禁出项均已校验）'
        Write-Warn $result.detail
        if ($RequireFullVerification) {
            throw ("需要完整版 7z.exe 才能完成安装包内容校验（发布/CI 门禁 -Strict）。" +
                "请安装 7-Zip 完整版并用 -SevenZipPath 指定 7z.exe。")
        }
    }

    Write-Note "通过（$(if ($result.verified) { $result.method } else { 'installer-nsi 结构级' })）：payload $($payloadTargets.Count) 条 File 指令，禁出项 0 命中"
    return $result
}

# R101：GPL 对应源码归档（source-archive.ps1）公共函数（archive-app-source/package-*/verify-artifacts 共用）。
. (Join-Path $PSScriptRoot 'source-archive.ps1')
